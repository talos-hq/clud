"""Check the step evidence from a single Soldr lint invocation (#3665)."""

from __future__ import annotations

import json
from dataclasses import dataclass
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


@dataclass(frozen=True)
class _Step:
    tool: _Tool
    target: str
    gate: str
    args: tuple[str, ...]


def parse_step(raw: object) -> _Step:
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
        return _Step(tool, "", "static", ())
    target = row.get("target")
    if not isinstance(target, str) or not target:
        raise ValueError("missing Rust target")
    if not isinstance(args, list) or not all(isinstance(arg, str) for arg in args):
        raise ValueError("invalid Rust step arguments")
    if tool is _Tool.FMT:
        if args != ["fmt", "--all", "--", "--check"]:
            raise ValueError("expected a workspace formatting check")
        return _Step(tool, target, "fmt", ())
    gate = f"rust/{target}/{tool.value}"
    if row.get("gate") != gate:
        raise ValueError(f"gate does not match tool and target {gate}")
    return _Step(tool, target, gate, tuple(cast(list[str], args)))


def _command_targets(step: _Step, host: str) -> set[str]:
    """Accept the full-workspace commands emitted by Soldr, including batched targets."""
    args = step.args
    if step.tool is _Tool.CLIPPY:
        if args[:3] != ("clippy", "--workspace", "--all-targets") or args[-3:] != (
            "--",
            "-D",
            "warnings",
        ):
            raise ValueError("expected workspace Clippy with warnings denied")
        target_args = args[3:-3]
    else:
        if args[:5] != ("dylint", "--all", "--", "--workspace", "--all-targets"):
            raise ValueError("expected workspace Dylint with all libraries")
        target_args = args[5:]
    if not target_args:
        return {host}
    targets: set[str] = set()
    tokens = iter(target_args)
    for token in tokens:
        if token == "--target":
            target = next(tokens, "")
        elif token.startswith("--target="):
            target = token.removeprefix("--target=")
        else:
            raise ValueError(f"unexpected scope argument {token}")
        if not target or target in targets:
            raise ValueError("missing or duplicate target argument")
        targets.add(target)
    return targets


def parse_gates(report: Path) -> set[str]:
    rows: object = json.loads(report.read_text(encoding="utf-8"))
    if not isinstance(rows, list):
        raise ValueError("expected a list of lint steps")
    observed: dict[str, _Step] = {}
    for row in cast(list[object], rows):
        step = parse_step(row)
        if step.gate in observed:
            raise ValueError(f"duplicate step {step.gate}")
        observed[step.gate] = step
    observed.pop("static", None)  # Soldr may append the separate Python lane.
    if "fmt" not in observed:
        raise ValueError("missing formatting check")
    host = observed["fmt"].target
    # Soldr expands a batched command into one row per target. Its argument
    # list must agree with the entire group, including the implicit host case.
    groups: dict[tuple[str, ...], set[str]] = {}
    for step in observed.values():
        if step.tool is not _Tool.FMT:
            groups.setdefault(step.args, set()).add(step.target)
    for step in observed.values():
        if step.tool is not _Tool.FMT and _command_targets(step, host) != groups[step.args]:
            raise ValueError(f"target arguments do not match {step.gate}")
    return set(observed)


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
