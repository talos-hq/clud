"""Pure report assembly and budget comparison for the idle CPU harness."""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from typing import NewType, TypedDict

CPU_MARGIN = 0.20
EVENT_LINE_SLACK = 1


#: Wire names of :class:`BenchMode` and :class:`ProcessRole`.
BenchModeText = NewType("BenchModeText", str)
ProcessRoleText = NewType("ProcessRoleText", str)


class BenchMode(Enum):
    DAEMON = "daemon"
    PTY = "pty"

    def to_wire(self) -> BenchModeText:
        return BenchModeText(self.value)


class ProcessRole(Enum):
    DAEMON = "daemon"
    CLIENT_ROOT = "client-root"
    CLIENT_WORKER = "client-worker"
    PTY_CLIENT = "pty-client"
    PTY_BACKEND = "pty-backend"
    PTY_HELPER = "pty-helper"

    def to_wire(self) -> ProcessRoleText:
        return ProcessRoleText(self.value)


@dataclass(frozen=True)
class ProcessSample:
    """Per-process CPU and context-switch measurement."""

    cpu_seconds: float | None = None
    ctx_switches: int | None = None
    create_time: float | None = None


class ProcessCostWire(TypedDict):
    role: ProcessRoleText
    pid: int
    cpu_seconds: float | None
    ctx_switches: int | float | None
    missing_at_end: bool


class TotalsWire(TypedDict):
    client_cpu_seconds: float
    daemon_cpu_seconds: float
    event_lines_appended: int


class IdleReportWire(TypedDict):
    head: str
    mode: BenchModeText
    timestamp: str
    sessions: int
    window_secs: float
    per_process: list[ProcessCostWire]
    totals: TotalsWire


def _delta(after: float | int | None, before: float | int | None) -> float | int | None:
    if after is None or before is None:
        return None
    return round(max(0, after - before), 9)


def assemble_report(
    *,
    head: str,
    timestamp: str,
    sessions: int,
    window_secs: float,
    roles: Mapping[int, ProcessRole],
    before: Mapping[int, ProcessSample],
    after: Mapping[int, ProcessSample],
    event_lines_before: int,
    event_lines_after: int,
    mode: BenchMode = BenchMode.DAEMON,
) -> IdleReportWire:
    """Build a stable, JSON-ready report from two synthetic or real samples."""
    per_process: list[ProcessCostWire] = []
    client_cpu_seconds = 0.0
    daemon_cpu_seconds = 0.0

    for pid, role in roles.items():
        start = before.get(pid, ProcessSample())
        end = after.get(pid, ProcessSample())
        cpu_seconds = _delta(end.cpu_seconds, start.cpu_seconds)
        ctx_switches = _delta(end.ctx_switches, start.ctx_switches)
        per_process.append(
            {
                "role": role.to_wire(),
                "pid": pid,
                "cpu_seconds": cpu_seconds,
                "ctx_switches": ctx_switches,
                "missing_at_end": pid not in after,
            }
        )
        if cpu_seconds is not None:
            if role is ProcessRole.DAEMON:
                daemon_cpu_seconds += float(cpu_seconds)
            else:
                client_cpu_seconds += float(cpu_seconds)

    return {
        "head": head,
        "mode": mode.to_wire(),
        "timestamp": timestamp,
        "sessions": sessions,
        "window_secs": window_secs,
        "per_process": per_process,
        "totals": {
            "client_cpu_seconds": client_cpu_seconds,
            "daemon_cpu_seconds": daemon_cpu_seconds,
            "event_lines_appended": max(0, event_lines_after - event_lines_before),
        },
    }


def parse_float(value: object) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise TypeError(f"expected numeric value, got {value!r}")
    return float(value)


def parse_int(value: object) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError(f"expected integer value, got {value!r}")
    return value


def parse_baseline_totals(raw: str) -> TotalsWire:
    """The only part of a saved report that the budget compares."""
    totals = json.loads(raw)["totals"]
    return {
        "client_cpu_seconds": parse_float(totals["client_cpu_seconds"]),
        "daemon_cpu_seconds": parse_float(totals["daemon_cpu_seconds"]),
        "event_lines_appended": parse_int(totals["event_lines_appended"]),
    }


def budget_violations(measured: TotalsWire, expected: TotalsWire) -> list[str]:
    """Return human-readable violations without doing I/O or exiting."""
    violations: list[str] = []

    for key, actual, budget in (
        ("client_cpu_seconds", measured["client_cpu_seconds"], expected["client_cpu_seconds"]),
        ("daemon_cpu_seconds", measured["daemon_cpu_seconds"], expected["daemon_cpu_seconds"]),
    ):
        limit = budget * (1 + CPU_MARGIN)
        if actual > limit:
            violations.append(f"{key} {actual:.6f} exceeds {limit:.6f} (baseline +20%)")

    event_limit = expected["event_lines_appended"] + EVENT_LINE_SLACK
    event_actual = measured["event_lines_appended"]
    if event_actual > event_limit:
        violations.append(
            f"event_lines_appended {event_actual} exceeds {event_limit} "
            f"(baseline +{EVENT_LINE_SLACK})"
        )
    return violations
