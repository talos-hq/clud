"""Check the step evidence from a single Soldr lint invocation (#3665)."""

from __future__ import annotations

import json
from enum import Enum
from pathlib import Path
from typing import cast

REPORT_ENV = "SOLDR_LINT_STEP_REPORT_PATH"


class _Status(Enum):
    PASSED = "passed"
    FAILED = "failed"
    SKIPPED = "skipped"
    MISSING = "missing"


class _Tool(Enum):
    STATIC = "bash"
    FMT = "fmt"
    CLIPPY = "clippy"
    DYLINT = "dylint"


def parse_gate(raw: object) -> str:
    if not isinstance(raw, dict):
        raise ValueError("invalid lint step")
    row = cast(dict[str, object], raw)
    if (
        _Status(row.get("status")) is not _Status.PASSED
        or type(row.get("exit_code")) is not int
        or row.get("exit_code") != 0
    ):
        raise ValueError("lint step did not pass")
    tool = _Tool(row.get("tool"))
    args = row.get("args")
    if tool is _Tool.STATIC and args == ["lint", "--static-only", "--within-soldr-lint"]:
        return "static"
    if not isinstance(args, list) or not args or args[0] != tool.value:
        raise ValueError("invalid Rust step arguments")
    if tool is _Tool.FMT:
        if "--check" not in args or "--all" not in args:
            raise ValueError("expected a formatting check")
        return "fmt"
    if "--workspace" not in args or "--all-targets" not in args:
        raise ValueError("expected the entire workspace and all targets")
    gate = f"rust/{row.get('target')}/{tool.value}"
    if row.get("gate") != gate:
        raise ValueError(f"gate does not match tool and target {gate}")
    return gate


def parse_gates(report: Path) -> set[str]:
    rows: object = json.loads(report.read_text(encoding="utf-8"))
    if not isinstance(rows, list):
        raise ValueError("expected a list of lint steps")
    observed: set[str] = set()
    for row in cast(list[object], rows):
        gate = parse_gate(row)
        if gate in observed:
            raise ValueError(f"duplicate step {gate}")
        observed.add(gate)
    observed.discard("static")  # Soldr may append the separate Python lane.
    return observed


def step_report_problem(report: Path, policy: Path) -> str | None:
    """Require a formatting check and every platform gate the Rust lane stamps."""
    from prooft.policy import Policy

    try:
        observed = parse_gates(report)
        rust = Policy.parse(policy.read_text(encoding="utf-8")).lane_gates("rust")
        expected = {gate.path for gate in rust if gate.path != "rust/all/lint"}
    except (OSError, ValueError) as exc:
        return f"invalid Soldr lint evidence ({exc})"
    if not expected or observed != expected | {"fmt"}:
        difference = observed ^ (expected | {"fmt"})
        return f"Soldr lint coverage mismatch ({', '.join(sorted(difference))})"
    return None
