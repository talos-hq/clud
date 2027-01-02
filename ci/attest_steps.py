"""Check the step evidence from a single Soldr lint invocation (#3665)."""

from __future__ import annotations

import json
import os
import re
import shlex
import stat
import time
from collections.abc import Mapping, Sequence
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


# The argument lists below are matched against Soldr's step report. Nothing here runs them.
_CLIPPY_SCOPE = (
    "clippy",
    "--workspace",
    "--all-targets",
)  # ci-lint: allow GEN-039 evidence, not a call
_DENY_WARNINGS = ("--", "-D", "warnings")
_DYLINT_SCOPE = (
    "dylint",
    "--all",
    "--",
    "--workspace",
    "--all-targets",
)  # ci-lint: allow GEN-039 evidence, not a call
# One compiler pass for both lint families (forge-ci/soldr#6015). Soldr always
# denies warnings in it, so its arguments have no `-D warnings`. The
# `--with-clippy=lib,bins` form limits our lint libraries and is not accepted.
_COMBINED_SCOPE = (
    "dylint",  # ci-lint: allow GEN-039 evidence, not a call
    "--with-clippy",
    *_DYLINT_SCOPE[1:],
)


@dataclass(frozen=True)
class _Step:
    tool: _Tool
    target: str
    gate: str
    args: tuple[str, ...]

    @property
    def combined(self) -> bool:
        """Whether one full-scope pass ran both Clippy and every Dylint library."""
        return self.args[: len(_COMBINED_SCOPE)] == _COMBINED_SCOPE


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
    if step.combined:
        target_args = args[len(_COMBINED_SCOPE) :]
    elif step.tool is _Tool.CLIPPY:
        if args[:3] != _CLIPPY_SCOPE or args[-3:] != _DENY_WARNINGS:
            raise ValueError("expected workspace Clippy with warnings denied")
        target_args = args[3:-3]
    else:
        if args[:5] != _DYLINT_SCOPE:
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


def _require_both_gates(observed: Mapping[str, _Step]) -> None:
    """Soldr reports a combined pass as one row per gate, never as only one of them."""
    halves: dict[str, set[_Tool]] = {}
    for step in observed.values():
        if step.combined:
            halves.setdefault(step.target, set()).add(step.tool)
    for target, tools in halves.items():
        if tools != {_Tool.CLIPPY, _Tool.DYLINT}:
            raise ValueError(f"combined pass reports only one gate for {target}")


def parse_gates(report: Path) -> dict[str, _Step]:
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
    _require_both_gates(observed)
    return observed


@dataclass(frozen=True)
class LintLog:
    """A Soldr log must be created by this attempt under its configured cache."""

    directory: Path
    existing: frozenset[str]
    started_ms: int

    @classmethod
    def begin(cls, env: Mapping[str, str]) -> LintLog:
        cache = Path(env.get("SOLDR_CACHE_DIR") or Path.home() / ".soldr")
        directory = cache.resolve() / "logs" / "porcelain"
        existing = frozenset(p.name for p in directory.glob("*-lint*.log"))
        return cls(directory, existing, time.time_ns() // 1_000_000)

    def read(self, output: Sequence[str]) -> list[str]:
        path = parse_log_path(output)
        if (
            path.parent != self.directory
            or path.name in self.existing
            or not re.fullmatch(r"[\w.-]+-lint(?:-\d+)?\.log", path.name)
            or path.resolve(strict=True) != path
        ):
            raise ValueError("unexpected or reused Soldr log path")
        info = path.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise ValueError("expected a regular Soldr log")
        with path.open("r", encoding="utf-8", errors="replace") as stream:
            if not os.path.samestat(info, os.fstat(stream.fileno())):
                raise ValueError("Soldr log changed while opening")
            lines = stream.read().splitlines()
        if lines[:3] != [
            "# soldr porcelain run log",
            "# schema_version: 2",
            "# command: soldr lint",
        ]:
            raise ValueError("invalid Soldr lint log header")
        marker = "# started_at_ms: "
        if len(lines) < 4 or not lines[3].startswith(marker):
            raise ValueError("missing Soldr log start time")
        if not self.started_ms <= int(lines[3][len(marker) :]) <= time.time_ns() // 1_000_000:
            raise ValueError("stale Soldr lint log")
        return lines


def parse_log_path(output: Sequence[str]) -> Path:
    records = [line for line in output if line.startswith("{")]
    if len(records) != 1:
        raise ValueError("expected one Soldr porcelain summary")
    raw: object = json.loads(records[0])
    if not isinstance(raw, dict):
        raise ValueError("invalid Soldr porcelain summary")
    summary = cast(dict[str, object], raw)
    path = summary.get("log_path")
    if (
        summary.get("status") != "ok"
        or summary.get("exit_code") != 0
        or summary.get("schema_version") != 2
        or not isinstance(path, str)
    ):
        raise ValueError("missing successful Soldr log")
    return Path(path)


@dataclass(frozen=True)
class _DylintSection:
    command: str
    lines: list[str]


@dataclass(frozen=True)
class DylintEvidence:
    target: str
    lines: Sequence[str]


def _dylint_sections(lines: Sequence[str]) -> dict[str, _DylintSection]:
    sections: dict[str, _DylintSection] = {}
    current: list[str] | None = None
    for line in lines:
        if line.startswith("# --- step "):
            current = None
            if line.startswith(("# --- step dylint", "# --- step clippy+dylint")):
                match = re.fullmatch(
                    r"# --- step ((?:clippy\+)?dylint[^:]*): .+ cargo (dylint .+) ---", line
                )
                if not match or match[1] in sections:
                    raise ValueError("invalid or duplicate Dylint header")
                current = []
                sections[match[1]] = _DylintSection(match[2], current)
        elif current is not None:
            current.append(line)
    return sections


def dylint_outputs(gates: Mapping[str, _Step], lines: Sequence[str]) -> list[DylintEvidence]:
    """Bind every complete command in the fresh step report to its own output."""
    sections = _dylint_sections(lines)
    outputs: list[DylintEvidence] = []
    for step in gates.values():
        if step.tool is not _Tool.DYLINT:
            continue
        scope = _COMBINED_SCOPE if step.combined else _DYLINT_SCOPE
        label = "clippy+dylint" if step.combined else "dylint"
        if len(step.args) != len(scope):
            label = f"{label} --target {step.target}"
        section = sections.pop(label, None)
        if section is None or section.command != shlex.join(step.args):
            raise ValueError(f"missing or mismatched Dylint output for {step.target}")
        outputs.append(DylintEvidence(step.target, section.lines))
    if sections or not outputs:
        raise ValueError("unexpected Dylint output coverage")
    return outputs


def verified_gates(report: Path, policy: Path) -> dict[str, _Step]:
    """Require a formatting check and every platform gate the Rust lane stamps."""
    from prooft.policy import Policy

    gates = parse_gates(report)
    rust = Policy.parse(policy.read_text(encoding="utf-8")).lane_gates("rust")
    expected = {gate.path for gate in rust if gate.path != "rust/all/lint"}
    if not expected or set(gates) != expected | {"fmt"}:
        difference = set(gates) ^ (expected | {"fmt"})
        raise ValueError(f"Soldr lint coverage mismatch ({', '.join(sorted(difference))})")
    return gates
